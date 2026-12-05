# Shared-primary lowering and structured CFG byte leases

> Archived: describes the removed pre-v2 compiler at `8906cbde`. Current implementation: [software execution](software-execution.md) and [JIT v2](jit-v2.md).

JIT 3.5D keys shared-primary code on mode bit 32 in addition to existing option
and instruction identity. Cold provider capability sampling selects it only
when private native memory is unavailable and shared memory is enabled. A later
private epoch selects a distinct node/region; option reset still clears Cache.
It is not an assumption that private direct-page authority is absent.

Each shared-primary scalar site calculates its guest address, then executes the
original inline shared tag/permission/region/monitor test, stripe acquisition,
canonical native operation and release. It avoids the unconditional private
Bias-TLB miss and two cold jumps. Shared failure/fault releases original ownership
before a cold private probe/native-operation island, then canonical Rust retry.
This fallback is required: a Guarded provider can still lend immutable constants,
and custom providers may expose direct pages without cpu_native_available.
Private-primary lowering retains its original layout. Both paths preserve guest
NZCV, x26 and writeback. Cold islands carry relocated miss/fault metadata; actual
Rust bridges still canonicalize the existing region register map.

Structured multi-early-exit affine loops now use cpu_native_shared_batch under
the original <=four-physical-page provider proof. Each early-exit pointer is
restricted to its one logical page; complete single-terminal loops divide four
logical pages among recurrent bases. Directional bounds include operand width
and stride. Original private-span admission is still attempted first: the
capability Boolean does not license skipping this API. If one complete iteration
crosses a page, old non-early loops retain their bounded 256-instruction fallback;
early-exit loops decline. Batch budget is at most 16,384 guest instructions and
4,096 iterations, also bounded by the caller's remaining credit.

The provider verifies canonical contiguous pointers, alias-unioned byte regions,
rights, monitor state and <=four physical pages before running. It holds original
RAII region guards through the batch. Inner ordinary operations therefore need
no per-operation RMW, while an opaque atomic callback remains excluded until the
lease ends. This is not unleased shared zero-RMW access: isolated shared scalar
sites still acquire/release original stripe bits. Removing references alone does
not prove atomic_update linearizability or page-token retirement.

No new ordinary store counter, fence, permission policy, coordinator, service
thread or production polling loop. Explicit atomics and local monitor semantics
remain at their existing boundaries. The larger bounded lease can delay another
actor on intersecting bytes; no deterministic winning order is promised. The
first measured version capped all bases at one page and 8,192 instructions; its
source, ELFs and 32-process cohort are retained separately from final tuning.

Compiler sites gain a Vec header for fault relocation and an optional boxed cold
private-code snapshot; generated shared-primary code includes a private fallback
island. They add compilation/allocation/text cost, not per-page state. Region
private-first group coalescing is skipped in shared-primary layout; inline shared
group coalescing and arbitrary internal diamonds remain unimplemented. Existing
jit_shared_memory/jit_shared_batches/jit_regions flags control these facilities;
no new fine environment variable. Whole-phase rollback uses paired product pins.

Tests compare full CPU/bytes/retirement at early exits, page boundaries, reverse
scans and disabled batches, class changes with identical instruction identity,
a direct-only custom provider, original live-register/host-x18 boundaries and
lease-vs-opaque-atomic payloads. TSan instruments the Rust/provider stress only;
generated native assembly and primary access are not fully instrumented by TSan.
