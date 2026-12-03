# Vulkan Context ownership and device admission

As of 2026-12-03, a Context routes calls to complete original instance/device
graphs. It no longer holds one mutex across all devices' native bodies.

`PreparedCall` reads the compact/legacy argument record once through CpuMemory.
Those same words select the graph, authenticate Wayland calls and enter Backend.
No guest pointer or page borrow survives preparation. Ordinary first-device
calls borrow the Context; only a different graph needs an owned Arc capability.
Invalid record sizes retain the original Vulkan error and memory faults retain
the original memory result.

The original Context retains a domain-to-graph table. Its RwLock covers only a
lookup/clone, publication or removal, never a device body. Each graph has the
existing exclusive Backend lease, readiness subscription and retirement state.
Instance/device creation moves newly created child graphs out of the local
Backend namespace into this table. IDs, object generations and native owners
are unchanged. Direct Backend users still use its local namespace implementation.

The isolated graph contains all its Rc/RefCell objects, scratch arrays, resource
dependencies, descriptor/recording state, submissions and compiler jobs.
`OwnedBackend: Send` permits moving that arena under its lease. It does not make
Object or its Rc/RefCell members Send/Sync. Instances, native devices, physical
properties, budgets and display capabilities already use thread-safe ownership.
The shared WSI and Wayland Surface capabilities now use Arc; compile-time tests
require every cross-graph capability to be Send + Sync.

Swapchain creation on a secondary device briefly snapshots the original
instance's surface capability, releases that graph, then leases its device.
The surface is installed only for the accepted call. The resulting swapchain
retains its own Arc; there is no persistent secondary surface cache to invalidate
across devices. Removing the original ID cannot free an accepted in-flight
capability or an existing swapchain. Surface acquisition never holds two graph
leases together.
The application's original Vulkan external synchronization responsibilities
remain unchanged.

The Session worker uses `PreparedCall::try_lock`. If its device or cold surface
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

The granularity is currently an original device graph. Calls on independent
devices can execute concurrently, including devices from one instance. Multiple
command pools/queues within one device still share its Backend lease because
their Rc resource graph and mutation state remain shared. This change does not
claim same-device recording scalability; that requires a separate resource and
recording ownership split.
