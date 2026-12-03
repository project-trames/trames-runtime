# Vulkan Context ownership and recording admission

As of 2026-12-03, a Context routes calls to complete original instance/device
graphs. It no longer holds one mutex across all devices' native bodies.

`PreparedCall` reads the compact/legacy argument record once through CpuMemory.
Those same words select the graph, authenticate Wayland calls and enter Backend.
No guest pointer or page borrow survives preparation. Ordinary first-device
calls borrow the Context; only a different graph needs an owned Arc capability.
Invalid record sizes retain the original Vulkan error and memory faults retain
the original memory result.

The original Context retains a domain-to-graph table. Its RwLock covers only a
lookup/clone, publication or removal, never a device body. Each graph has an arena RwLock, readiness subscription and retirement state.
Controls take its write lease; admitted recording takes its read lease and the
original command pool’s exclusive scratch lease.
Instance/device creation moves newly created child graphs out of the local
Backend namespace into this table. IDs, object generations and native owners
are unchanged. Direct Backend users still use its local namespace implementation.

The graph owns resources, scratch, descriptor state, submissions and compiler
jobs. Resource/dependency capabilities use Arc, while Object deliberately remains
!Send/!Sync. Only the private OwnedBackend envelope implements Send and Sync:
shared entry is restricted to the audited Recorder interface, under both the
arena read lease and the original command pool lease. No object borrow escapes.

Command-buffer state retains local RefCell borrowing: one pool lease excludes
all simultaneous accesses to that command graph. Resource ObjectCell borrows
use relaxed atomic alias bookkeeping, with data ordering supplied by the outer
arena RwLock. Resource mutation requires the write lease. These cells are not
independently Sync; their UnsafeCell access relies on this explicit envelope.
Arc ownership makes shared-resource retain/release atomic. Descriptor-pool
recording-interest membership is the actual shared mutation during independent
pool recording, and has its own mutex. No per-field data barriers or global
recording lock are added. The scoped arc_with_non_send_sync lint allowance
reflects this private ownership contract, rather than claiming Object is Sync.

Swapchain creation on a secondary device briefly snapshots the original
instance's surface capability, releases that graph, then leases its device.
The surface is installed only for the accepted call. The resulting swapchain
retains its own Arc; there is no persistent secondary surface cache to invalidate
across devices. Removing the original ID cannot free an accepted in-flight
capability or an existing swapchain. Surface acquisition never holds two graph
leases together.
The application's original Vulkan external synchronization responsibilities
remain unchanged.

The Session worker first tries recording admission, then uses
`PreparedCall::try_lock` for controls. If its pool, device or cold surface
lookup is busy, it subscribes to those actual resources and retries admission
before parking. No worker blocks on another device's native body. Job poll,
deadline, compiler subscription and abandonment route by the original job's
domain. Per-call transfer metrics come from that same graph.

Each graph participates in the existing display suspension fence. Closing the
original Context arms every graph's existing retirement mechanism; an active
lease defers retirement to its unlock notification. A closing/publication
handshake also covers graphs created by calls already in progress. Finished
child graphs are removed from routing, while held capabilities keep their
original owner alive. No polling bus, coordinator or resource thread is added.

Recording-only operations and EndCommandBuffer can execute concurrently across
pools of one device. Both compact tape (277) and legacy batch (276) snapshot and
preflight the complete packet before replay. The command capability is resolved
once and borrowed across frames; tape/data/packet scratch belongs to that pool.
Original resource, state, permission and driver validation remains in place.

Controls, reset, descriptor updates, submit, retirement and secondary command
observation (219) require the arena write lease. A packet containing 219 falls
back before any native effects. Replay errors return the original result; they
never retry partially executed frames. EndCommandBuffer no longer reaps unrelated
submissions: it finalizes its own command only. Submission/resource/query controls
retain collection; ending a recording is not a GPU completion observation.

Busy admission does not notify readiness merely for dropping a temporary arena
read lease: that could repeatedly wake a waiter while its pool is still held.
Completed recording notifies after releasing the pool and arena. Session arms
its existing subscription, retries, then parks; no polling or service thread is
introduced. Host TRAMES_VULKAN_TRACE retains the exclusive diagnostic path so
existing per-entry/error tracing remains intact. The acceleration rollback also
retains the exclusive path. This is recording concurrency, not parallel control
or queue submission, and does not change Vulkan external synchronization duties.
